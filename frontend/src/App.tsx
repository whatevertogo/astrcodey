import { lazy, Suspense, useCallback, useEffect } from 'react'
import { useAppStore } from './store/conversation'
import { useNavigationStore, type MainView } from './store/navigation'
import { useWorkspaceStore } from './store/workspace'
import { toolCallIsTerminal } from './services/types'
import Sidebar from './components/Sidebar/Sidebar'
import ChatView from './components/Chat/ChatView'
import ConnectingScreen from './components/ConnectingScreen'
import ErrorBoundary from './components/ErrorBoundary'
import TransientHintDialog from './components/TransientHintDialog'
import CommandPalette from './components/CommandPalette/CommandPalette'
import { WindowTitleBar } from './components/layout/WindowTitleBar'
import { usePaneResize } from './hooks/usePaneResize'
import { compareSessionsByLastUsed } from './components/Sidebar/projectFolderOrder'

const ExtensionWorkbenchHost = lazy(
  () => import('./components/Workbench/ExtensionWorkbenchHost')
)
const PluginsPage = lazy(() => import('./components/Plugins/PluginsPage'))
const SettingsPage = lazy(() => import('./components/Settings/SettingsPage'))
const WorkspaceDock = lazy(
  () => import('./components/WorkspaceDock/WorkspaceDock')
)

const SIDEBAR_WIDTH_STORAGE_KEY = 'astrcode-sidebar-width'
const DOCK_WIDTH_STORAGE_KEY = 'astrcode-dock-width'

function DeferredViewFallback() {
  return (
    <div className="flex min-h-0 flex-1 items-center justify-center bg-panel-bg text-[13px] text-text-muted">
      正在加载…
    </div>
  )
}

export default function App() {
  const connectionStatus = useAppStore((s) => s.connectionStatus)
  const initServer = useAppStore((s) => s.initServer)
  const sessions = useAppStore((s) => s.sessions)
  const activeSessionId = useAppStore((s) => s.activeSessionId)
  const workingDir = useAppStore((s) => s.workingDir)
  const blocks = useAppStore((s) => s.blocks)
  const phase = useAppStore((s) => s.control?.phase ?? 'idle')
  const switchSession = useAppStore((s) => s.switchSession)
  const createSession = useAppStore((s) => s.createSession)
  const executeExtensionCommand = useAppStore((s) => s.executeExtensionCommand)
  const unsupportedLogCount = useAppStore((s) => s.unsupportedLogCount)
  const corruptLogCount = useAppStore((s) => s.corruptLogCount)
  const scheduleWorkspaceRefresh = useWorkspaceStore(
    (s) => s.scheduleWorkspaceRefresh
  )

  const mainView = useNavigationStore((s) => s.mainView)
  const navigate = useNavigationStore((s) => s.navigate)
  const recordSessionVisit = useNavigationStore((s) => s.recordSessionVisit)
  const goBack = useNavigationStore((s) => s.goBack)
  const goForward = useNavigationStore((s) => s.goForward)
  const toggleCommandPalette = useNavigationStore((s) => s.toggleCommandPalette)
  const dockOpen = useNavigationStore((s) => s.dockOpen)
  const dockMaximized = useNavigationStore((s) => s.dockMaximized)
  const toggleDock = useNavigationStore((s) => s.toggleDock)

  const {
    width: sidebarWidth,
    isOpen: isSidebarOpen,
    toggle: toggleSidebar,
    onResizeStart: onSidebarResizeStart,
    isResizing: isSidebarResizing,
  } = usePaneResize({
    storageKey: SIDEBAR_WIDTH_STORAGE_KEY,
    side: 'left',
    defaultWidth: 256,
    minWidth: 216,
    maxWidth: 360,
    defaultOpen: true,
  })

  const {
    width: dockWidth,
    onResizeStart: onDockResizeStart,
    isResizing: isDockResizing,
  } = usePaneResize({
    storageKey: DOCK_WIDTH_STORAGE_KEY,
    side: 'right',
    defaultWidth: 520,
    minWidth: 340,
    maxWidth: 960,
    defaultOpen: false,
  })

  const isResizing = isSidebarResizing || isDockResizing

  useEffect(() => {
    void initServer()
  }, [initServer])

  useEffect(() => {
    if (activeSessionId) {
      recordSessionVisit(activeSessionId)
    }
  }, [activeSessionId, recordSessionVisit])

  // Event-driven workspace sync: refresh changed files & open tabs on turn completion,
  // settled mutating tool calls, or window refocus (no OS file watcher needed).
  const settledMutationCount = blocks.reduce((count, block) => {
    if (
      block.kind === 'toolCall' &&
      toolCallIsTerminal(block.status) &&
      (block.name === 'write' ||
        block.name === 'edit' ||
        block.name === 'patch' ||
        block.name === 'shell')
    ) {
      return count + 1
    }
    return count
  }, 0)

  useEffect(() => {
    if (!activeSessionId) return
    scheduleWorkspaceRefresh(activeSessionId)
  }, [activeSessionId, phase, settledMutationCount, scheduleWorkspaceRefresh])

  useEffect(() => {
    if (!activeSessionId) return
    let lastFocusRefreshAt = 0
    const handleFocus = () => {
      const now = Date.now()
      if (now - lastFocusRefreshAt < 3000) return
      lastFocusRefreshAt = now
      scheduleWorkspaceRefresh(activeSessionId)
    }
    window.addEventListener('focus', handleFocus)
    return () => window.removeEventListener('focus', handleFocus)
  }, [activeSessionId, scheduleWorkspaceRefresh])

  useEffect(() => {
    const handleGlobalKeyDown = (event: KeyboardEvent) => {
      const mod = event.metaKey || event.ctrlKey
      if (!mod || event.altKey) return
      const key = event.key.toLowerCase()
      if (key === 'k') {
        event.preventDefault()
        toggleCommandPalette()
      } else if (key === 'b' && !event.shiftKey) {
        event.preventDefault()
        toggleSidebar()
      } else if (event.key === '\\') {
        event.preventDefault()
        toggleDock()
      }
    }
    window.addEventListener('keydown', handleGlobalKeyDown)
    return () => window.removeEventListener('keydown', handleGlobalKeyDown)
  }, [toggleCommandPalette, toggleDock, toggleSidebar])

  const openView = useCallback(
    (view: MainView) => {
      navigate(view, activeSessionId)
    },
    [activeSessionId, navigate]
  )

  const handleOpenSession = useCallback(
    (sessionId: string) => {
      navigate({ kind: 'chat' }, sessionId)
      void switchSession(sessionId)
    },
    [navigate, switchSession]
  )

  const handleGoBack = useCallback(() => {
    const target = goBack()
    if (!target) return
    if (
      target.view.kind === 'chat' &&
      target.sessionId &&
      target.sessionId !== activeSessionId
    ) {
      void switchSession(target.sessionId)
    }
  }, [activeSessionId, goBack, switchSession])

  const handleGoForward = useCallback(() => {
    const target = goForward()
    if (!target) return
    if (
      target.view.kind === 'chat' &&
      target.sessionId &&
      target.sessionId !== activeSessionId
    ) {
      void switchSession(target.sessionId)
    }
  }, [activeSessionId, goForward, switchSession])

  const handleCreateConversation = useCallback(() => {
    const recentSession =
      sessions.length > 0
        ? sessions.reduce((latest, session) =>
            compareSessionsByLastUsed(session, latest) < 0 ? session : latest
          )
        : undefined
    const targetDir =
      workingDir ??
      sessions.find((session) => session.sessionId === activeSessionId)
        ?.workingDir ??
      recentSession?.workingDir ??
      null
    if (targetDir) {
      openView({ kind: 'chat' })
      void createSession(targetDir)
    }
  }, [activeSessionId, createSession, openView, sessions, workingDir])

  if (connectionStatus !== 'connected') {
    return <ConnectingScreen />
  }

  const showCenterPane = !(dockOpen && dockMaximized)

  return (
    <ErrorBoundary>
      <div className="flex h-full min-h-0 flex-col overflow-hidden bg-app-bg text-text-primary">
        <WindowTitleBar
          onNewConversation={handleCreateConversation}
          onOpenSearch={toggleCommandPalette}
          onToggleSidebar={toggleSidebar}
          onToggleDock={toggleDock}
          onOpenPlugins={() => openView({ kind: 'plugins' })}
          onOpenSettings={() => openView({ kind: 'settings' })}
        />
        <div
          className={`flex min-h-0 flex-1 overflow-hidden p-1.5 pt-1${isResizing ? ' select-none' : ''}`}
        >
          {isSidebarOpen && (
            <button
              type="button"
              aria-label="关闭边栏"
              className="fixed inset-0 z-30 bg-overlay-backdrop md:hidden"
              onClick={toggleSidebar}
            />
          )}
          {isSidebarOpen && (
            <div
              className="fixed inset-y-0 left-0 z-40 min-h-0 min-w-0 flex-none shadow-surface-lg md:static md:z-auto md:shadow-none"
              style={{ width: sidebarWidth, maxWidth: 'calc(100vw - 64px)' }}
            >
              <Sidebar
                activeView={mainView}
                onToggleSidebar={toggleSidebar}
                onGoBack={handleGoBack}
                onGoForward={handleGoForward}
                onOpenChat={() => openView({ kind: 'chat' })}
                onSelectSession={handleOpenSession}
                onOpenExtensionView={(extensionId, viewId) =>
                  openView({ kind: 'extension', extensionId, viewId })
                }
                onOpenPlugins={() => openView({ kind: 'plugins' })}
                onOpenSettings={() => openView({ kind: 'settings' })}
              />
            </div>
          )}
          {isSidebarOpen && (
            <div
              role="separator"
              aria-orientation="vertical"
              aria-label="调整侧边栏宽度"
              className="group relative z-10 hidden w-2 flex-none cursor-col-resize items-center justify-center md:flex"
              onPointerDown={onSidebarResizeStart}
            >
              <span
                className={`h-full w-[2px] rounded-full transition-colors duration-150 ${
                  isSidebarResizing
                    ? 'bg-accent/70'
                    : 'bg-transparent group-hover:bg-border-strong'
                }`}
              />
            </div>
          )}

          {showCenterPane && (
            <div className="relative flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden rounded-xl border border-border bg-panel-bg shadow-soft">
              {(unsupportedLogCount > 0 || corruptLogCount > 0) && (
                <div
                  role="status"
                  className="shrink-0 border-b border-warning/20 bg-warning-soft px-3 py-1.5 text-[12px] text-warning"
                >
                  {unsupportedLogCount > 0 && (
                    <p>
                      {unsupportedLogCount}{' '}
                      个会话因日志格式不兼容未显示，请使用兼容版本打开。
                    </p>
                  )}
                  {corruptLogCount > 0 && (
                    <p>{corruptLogCount} 个会话因日志损坏未显示。</p>
                  )}
                </div>
              )}
              <Suspense fallback={<DeferredViewFallback />}>
                {mainView.kind === 'extension' && (
                  <ExtensionWorkbenchHost
                    extensionId={mainView.extensionId}
                    viewId={mainView.viewId}
                    isSidebarOpen={isSidebarOpen}
                    onToggleSidebar={toggleSidebar}
                    onOpenPlugins={() => openView({ kind: 'plugins' })}
                    onOpenSession={handleOpenSession}
                  />
                )}
                {mainView.kind === 'plugins' && (
                  <PluginsPage
                    isSidebarOpen={isSidebarOpen}
                    onToggleSidebar={toggleSidebar}
                    onOpenSettings={() => openView({ kind: 'settings' })}
                    onOpenExtensionView={(extensionId, viewId) =>
                      openView({ kind: 'extension', extensionId, viewId })
                    }
                  />
                )}
                {mainView.kind === 'settings' && (
                  <SettingsPage
                    isSidebarOpen={isSidebarOpen}
                    onToggleSidebar={toggleSidebar}
                    onOpenPlugins={() => openView({ kind: 'plugins' })}
                  />
                )}
                {mainView.kind === 'chat' && (
                  <ChatView
                    isSidebarOpen={isSidebarOpen}
                    onToggleSidebar={toggleSidebar}
                  />
                )}
              </Suspense>
              <TransientHintDialog />
            </div>
          )}

          {dockOpen && showCenterPane && (
            <div
              role="separator"
              aria-orientation="vertical"
              aria-label="调整工作区面板宽度"
              className="group relative z-10 hidden w-2 flex-none cursor-col-resize items-center justify-center lg:flex"
              onPointerDown={onDockResizeStart}
            >
              <span
                className={`h-full w-[2px] rounded-full transition-colors duration-150 ${
                  isDockResizing
                    ? 'bg-accent/70'
                    : 'bg-transparent group-hover:bg-border-strong'
                }`}
              />
            </div>
          )}

          {dockOpen && (
            <div
              className={
                dockMaximized
                  ? 'flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden rounded-xl border border-border bg-editor-bg shadow-soft'
                  : 'fixed inset-y-1.5 right-1.5 z-40 flex min-h-0 min-w-0 flex-col overflow-hidden rounded-xl border border-border bg-editor-bg shadow-surface-lg lg:static lg:z-auto lg:flex-none lg:shadow-soft'
              }
              style={
                dockMaximized
                  ? undefined
                  : {
                      width: dockWidth,
                      maxWidth: 'min(62vw, calc(100vw - 24px))',
                    }
              }
            >
              <Suspense fallback={<DeferredViewFallback />}>
                <WorkspaceDock />
              </Suspense>
            </div>
          )}

          <CommandPalette
            onNewConversation={handleCreateConversation}
            onSelectSession={handleOpenSession}
            onOpenExtensionView={(extensionId, viewId) =>
              openView({ kind: 'extension', extensionId, viewId })
            }
            onOpenPlugins={() => openView({ kind: 'plugins' })}
            onOpenSettings={() => openView({ kind: 'settings' })}
            onToggleDock={toggleDock}
            onRunCommand={(commandName) => {
              openView({ kind: 'chat' })
              void executeExtensionCommand(commandName)
            }}
          />
        </div>
      </div>
    </ErrorBoundary>
  )
}
