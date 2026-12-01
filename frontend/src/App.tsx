import { lazy, Suspense, useEffect, useState } from 'react'
import { useAppStore } from './store/conversation'
import Sidebar from './components/Sidebar/Sidebar'
import ChatView from './components/Chat/ChatView'
import ConnectingScreen from './components/ConnectingScreen'
import ErrorBoundary from './components/ErrorBoundary'
import TransientHintDialog from './components/TransientHintDialog'
import { useSidebarResize } from './hooks/useSidebarResize'

const ExtensionWorkbenchHost = lazy(
  () => import('./components/Workbench/ExtensionWorkbenchHost')
)
const PluginsPage = lazy(() => import('./components/Plugins/PluginsPage'))
const SettingsPage = lazy(() => import('./components/Settings/SettingsPage'))

export type MainView =
  | { kind: 'chat' }
  | { kind: 'plugins' }
  | { kind: 'settings' }
  | { kind: 'extension'; extensionId: string; viewId: string }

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
  const switchSession = useAppStore((s) => s.switchSession)
  const unsupportedLogCount = useAppStore((s) => s.unsupportedLogCount)
  const corruptLogCount = useAppStore((s) => s.corruptLogCount)
  const [mainView, setMainView] = useState<MainView>({ kind: 'chat' })

  const { width, isOpen, toggle, onResizeStart, isResizing } =
    useSidebarResize()

  useEffect(() => {
    void initServer()
  }, [initServer])

  if (connectionStatus !== 'connected') {
    return <ConnectingScreen />
  }

  return (
    <ErrorBoundary>
      <div
        className={`flex h-full min-h-0 overflow-hidden bg-app-bg text-text-primary${isResizing ? ' select-none' : ''}`}
      >
        {isOpen && (
          <button
            type="button"
            aria-label="关闭边栏"
            className="fixed inset-0 z-30 bg-overlay-backdrop md:hidden"
            onClick={toggle}
          />
        )}
        {isOpen && (
          <div
            className="fixed inset-y-0 left-0 z-40 min-h-0 min-w-0 flex-none shadow-surface-lg md:static md:z-auto md:shadow-none"
            style={{ width, maxWidth: 'calc(100vw - 64px)' }}
          >
            <Sidebar
              activeView={mainView}
              onToggleSidebar={toggle}
              onOpenChat={() => setMainView({ kind: 'chat' })}
              onOpenExtensionView={(extensionId, viewId) =>
                setMainView({ kind: 'extension', extensionId, viewId })
              }
              onOpenPlugins={() => setMainView({ kind: 'plugins' })}
              onOpenSettings={() => setMainView({ kind: 'settings' })}
            />
          </div>
        )}
        {isOpen && (
          <div
            className={`relative z-10 hidden w-px flex-none cursor-col-resize bg-border transition-colors duration-100 hover:bg-border-strong md:block ${isResizing ? 'bg-border-strong' : ''}`}
            onPointerDown={onResizeStart}
          />
        )}
        <div className="relative flex min-h-0 min-w-0 flex-1 flex-col">
          {(unsupportedLogCount > 0 || corruptLogCount > 0) && (
            <div
              role="status"
              className="shrink-0 border-b border-warning/20 bg-warning-soft px-3 py-2 text-[13px] text-warning"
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
                isSidebarOpen={isOpen}
                onToggleSidebar={toggle}
                onOpenPlugins={() => setMainView({ kind: 'plugins' })}
                onOpenSession={(sessionId) => {
                  void switchSession(sessionId)
                  setMainView({ kind: 'chat' })
                }}
              />
            )}
            {mainView.kind === 'plugins' && (
              <PluginsPage
                isSidebarOpen={isOpen}
                onToggleSidebar={toggle}
                onOpenSettings={() => setMainView({ kind: 'settings' })}
                onOpenExtensionView={(extensionId, viewId) =>
                  setMainView({ kind: 'extension', extensionId, viewId })
                }
              />
            )}
            {mainView.kind === 'settings' && (
              <SettingsPage
                isSidebarOpen={isOpen}
                onToggleSidebar={toggle}
                onOpenPlugins={() => setMainView({ kind: 'plugins' })}
              />
            )}
            {mainView.kind === 'chat' && (
              <ChatView isSidebarOpen={isOpen} onToggleSidebar={toggle} />
            )}
          </Suspense>
          <TransientHintDialog />
        </div>
      </div>
    </ErrorBoundary>
  )
}
