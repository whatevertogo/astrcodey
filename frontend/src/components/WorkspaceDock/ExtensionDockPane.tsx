import { lazy, Suspense } from 'react'
import { useAppStore } from '../../store/conversation'
import { useNavigationStore } from '../../store/navigation'

const ExtensionWorkbenchHost = lazy(
  () => import('../Workbench/ExtensionWorkbenchHost')
)

export function ExtensionDockPane({
  extensionId,
  viewId,
}: {
  extensionId: string
  viewId: string
}) {
  return (
    <Suspense
      fallback={
        <div className="flex flex-1 items-center justify-center text-[12.5px] text-text-muted">
          正在加载扩展面板…
        </div>
      }
    >
      <ExtensionWorkbenchHost
        extensionId={extensionId}
        viewId={viewId}
        isSidebarOpen={true}
        onToggleSidebar={() => {}}
        onOpenPlugins={() => {
          useNavigationStore
            .getState()
            .navigate(
              { kind: 'plugins' },
              useAppStore.getState().activeSessionId
            )
        }}
        onOpenSession={(sessionId) => {
          useNavigationStore.getState().navigate({ kind: 'chat' }, sessionId)
          void useAppStore.getState().switchSession(sessionId)
        }}
        embedded
      />
    </Suspense>
  )
}
