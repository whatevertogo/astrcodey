import { lazy, Suspense } from 'react'
import { toolCallIsTerminal } from '../../services/types'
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
  // Bump refreshSignal whenever tool calls settle or turn completes so session-scoped
  // extension views (e.g. Implementation Plan) stay live without manual polling.
  const settledToolCount = useAppStore((state) =>
    state.blocks.reduce(
      (count, block) =>
        block.kind === 'toolCall' && toolCallIsTerminal(block.status)
          ? count + 1
          : count,
      0
    )
  )
  const phase = useAppStore((state) => state.control?.phase ?? 'idle')
  const refreshSignal = settledToolCount * 2 + (phase === 'idle' ? 1 : 0)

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
        refreshSignal={refreshSignal}
      />
    </Suspense>
  )
}
