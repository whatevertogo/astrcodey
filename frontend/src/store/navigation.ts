import { create } from 'zustand'

export type MainView =
  | { kind: 'chat' }
  | { kind: 'plugins' }
  | { kind: 'settings' }
  | { kind: 'extension'; extensionId: string; viewId: string }

export interface NavigationEntry {
  view: MainView
  sessionId: string | null
}

function viewsEqual(a: MainView, b: MainView): boolean {
  if (a.kind !== b.kind) return false
  if (a.kind === 'extension' && b.kind === 'extension') {
    return a.extensionId === b.extensionId && a.viewId === b.viewId
  }
  return true
}

function entriesEqual(a: NavigationEntry, b: NavigationEntry): boolean {
  return viewsEqual(a.view, b.view) && a.sessionId === b.sessionId
}

const MAX_HISTORY_ENTRIES = 64

export interface NavigationState {
  mainView: MainView
  history: NavigationEntry[]
  historyIndex: number
  commandPaletteOpen: boolean
  dockOpen: boolean
  dockMaximized: boolean

  navigate: (view: MainView, sessionId: string | null) => void
  recordSessionVisit: (sessionId: string | null) => void
  canGoBack: () => boolean
  canGoForward: () => boolean
  goBack: () => NavigationEntry | null
  goForward: () => NavigationEntry | null
  openCommandPalette: () => void
  closeCommandPalette: () => void
  toggleCommandPalette: () => void
  setDockOpen: (open: boolean) => void
  toggleDock: () => void
  setDockMaximized: (maximized: boolean) => void
  toggleDockMaximized: () => void
}

function pushHistoryEntry(
  history: NavigationEntry[],
  historyIndex: number,
  entry: NavigationEntry
): { history: NavigationEntry[]; historyIndex: number } {
  const current = history[historyIndex]
  if (current && entriesEqual(current, entry)) {
    return { history, historyIndex }
  }
  const next = history.slice(0, historyIndex + 1)
  next.push(entry)
  if (next.length > MAX_HISTORY_ENTRIES) {
    next.splice(0, next.length - MAX_HISTORY_ENTRIES)
  }
  return { history: next, historyIndex: next.length - 1 }
}

export const useNavigationStore = create<NavigationState>((set, get) => ({
  mainView: { kind: 'chat' },
  history: [{ view: { kind: 'chat' }, sessionId: null }],
  historyIndex: 0,
  commandPaletteOpen: false,
  dockOpen: false,
  dockMaximized: false,

  navigate(view, sessionId) {
    set((state) => {
      const entry: NavigationEntry = { view, sessionId }
      const { history, historyIndex } = pushHistoryEntry(
        state.history,
        state.historyIndex,
        entry
      )
      return {
        mainView: view,
        history,
        historyIndex,
      }
    })
  },

  recordSessionVisit(sessionId) {
    set((state) => {
      if (state.mainView.kind !== 'chat') return state
      const current = state.history[state.historyIndex]
      if (
        current &&
        current.view.kind === 'chat' &&
        current.sessionId === null
      ) {
        const nextHistory = state.history.slice()
        nextHistory[state.historyIndex] = {
          view: { kind: 'chat' },
          sessionId,
        }
        return { history: nextHistory }
      }
      const { history, historyIndex } = pushHistoryEntry(
        state.history,
        state.historyIndex,
        { view: { kind: 'chat' }, sessionId }
      )
      return { history, historyIndex }
    })
  },

  canGoBack() {
    return get().historyIndex > 0
  },

  canGoForward() {
    const state = get()
    return state.historyIndex < state.history.length - 1
  },

  goBack() {
    const state = get()
    if (state.historyIndex <= 0) return null
    const nextIndex = state.historyIndex - 1
    const target = state.history[nextIndex]
    set({
      historyIndex: nextIndex,
      mainView: target.view,
    })
    return target
  },

  goForward() {
    const state = get()
    if (state.historyIndex >= state.history.length - 1) return null
    const nextIndex = state.historyIndex + 1
    const target = state.history[nextIndex]
    set({
      historyIndex: nextIndex,
      mainView: target.view,
    })
    return target
  },

  openCommandPalette() {
    set({ commandPaletteOpen: true })
  },

  closeCommandPalette() {
    set({ commandPaletteOpen: false })
  },

  toggleCommandPalette() {
    set((state) => ({ commandPaletteOpen: !state.commandPaletteOpen }))
  },

  setDockOpen(open) {
    set((state) => ({
      dockOpen: open,
      dockMaximized: open ? state.dockMaximized : false,
    }))
  },

  toggleDock() {
    set((state) => ({
      dockOpen: !state.dockOpen,
      dockMaximized: !state.dockOpen ? state.dockMaximized : false,
    }))
  },

  setDockMaximized(maximized) {
    set((state) => ({
      dockOpen: maximized ? true : state.dockOpen,
      dockMaximized: maximized,
    }))
  },

  toggleDockMaximized() {
    set((state) => ({
      dockOpen: true,
      dockMaximized: !state.dockMaximized,
    }))
  },
}))
