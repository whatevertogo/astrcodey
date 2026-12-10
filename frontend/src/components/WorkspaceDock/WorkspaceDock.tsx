import { cn } from '../../lib/utils'
import { useAppStore } from '../../store/conversation'
import { useNavigationStore } from '../../store/navigation'
import {
  selectSessionActiveTabId,
  selectSessionTabs,
  useWorkspaceStore,
  type DockTab,
} from '../../store/workspace'
import { FileTypeBadge } from '../ui/FileTypeBadge'
import { Icon, IconButton } from '../ui'
import { resolveWorkbenchIcon } from '../Workbench/resolveWorkbenchIcon'
import { CodeEditorPane } from './CodeEditorPane'
import { DiffReviewPane } from './DiffReviewPane'
import { ExtensionDockPane } from './ExtensionDockPane'
import { WorkspaceDockLauncher } from './WorkspaceDockLauncher'

function renderDockTab(
  tab: DockTab,
  sessionId: string | null,
  workingDir: string | null
) {
  switch (tab.kind) {
    case 'file':
      return sessionId ? (
        <CodeEditorPane
          key={`${sessionId}:${tab.path}`}
          sessionId={sessionId}
          workingDir={workingDir}
          path={tab.path}
        />
      ) : null
    case 'diff':
      return sessionId ? (
        <DiffReviewPane key={`${sessionId}:diff`} sessionId={sessionId} />
      ) : null
    case 'extension':
      return (
        <ExtensionDockPane
          key={`${tab.extensionId}:${tab.viewId}`}
          extensionId={tab.extensionId}
          viewId={tab.viewId}
        />
      )
  }
}

function TabIcon({ tab }: { tab: DockTab }) {
  if (tab.kind === 'file') {
    return <FileTypeBadge path={tab.path} />
  }
  if (tab.kind === 'diff') {
    return <Icon name="diff" size={13} className="shrink-0 text-accent" />
  }
  return (
    <Icon
      name={resolveWorkbenchIcon(tab.icon)}
      size={13}
      className="shrink-0 text-text-muted"
    />
  )
}

export default function WorkspaceDock() {
  const activeSessionId = useAppStore((s) => s.activeSessionId)
  const workingDir = useAppStore((s) => s.workingDir)
  const dockMaximized = useNavigationStore((s) => s.dockMaximized)
  const toggleDockMaximized = useNavigationStore((s) => s.toggleDockMaximized)
  const setDockOpen = useNavigationStore((s) => s.setDockOpen)

  const tabs = useWorkspaceStore((state) =>
    selectSessionTabs(state, activeSessionId)
  )
  const activeTabId = useWorkspaceStore((state) =>
    selectSessionActiveTabId(state, activeSessionId)
  )
  const selectTab = useWorkspaceStore((s) => s.selectTab)
  const openLauncher = useWorkspaceStore((s) => s.openLauncher)
  const closeTab = useWorkspaceStore((s) => s.closeTab)
  const openDiff = useWorkspaceStore((s) => s.openDiff)

  const activeTab = activeTabId
    ? (tabs.find((tab) => tab.id === activeTabId) ?? null)
    : null
  const isLauncherActive = activeTab === null

  return (
    <aside
      aria-label="工作区面板"
      className="flex h-full min-h-0 min-w-0 flex-1 flex-col overflow-hidden bg-editor-bg text-text-primary"
    >
      <div className="flex h-10 shrink-0 items-center justify-between gap-2 border-b border-border bg-panel-bg/85 px-2">
        <div className="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto">
          {tabs.map((tab) => {
            const isActive = activeTab?.id === tab.id
            return (
              <div
                key={tab.id}
                className={cn(
                  'group flex h-7 max-w-[200px] shrink-0 items-center gap-1.5 rounded-md border px-2 text-[12px] transition-colors',
                  isActive
                    ? 'border-border-strong bg-surface text-text-primary'
                    : 'border-transparent text-text-secondary hover:bg-surface-muted hover:text-text-primary'
                )}
              >
                <button
                  type="button"
                  className="flex min-w-0 flex-1 items-center gap-1.5 text-left outline-none"
                  onClick={() => {
                    if (activeSessionId) selectTab(activeSessionId, tab.id)
                  }}
                  title={tab.kind === 'file' ? tab.path : tab.title}
                >
                  <TabIcon tab={tab} />
                  <span className="truncate font-medium">{tab.title}</span>
                  {tab.kind === 'file' && tab.dirty ? (
                    <span
                      className="h-1.5 w-1.5 shrink-0 rounded-full bg-accent"
                      title="有未保存更改"
                    />
                  ) : null}
                </button>
                <button
                  type="button"
                  aria-label={`关闭 ${tab.title}`}
                  className="inline-flex h-4 w-4 shrink-0 items-center justify-center rounded text-text-muted opacity-60 transition-opacity hover:bg-surface-muted hover:text-text-primary hover:opacity-100"
                  onClick={() => {
                    if (activeSessionId) closeTab(activeSessionId, tab.id)
                  }}
                >
                  <Icon name="close" size={11} />
                </button>
              </div>
            )
          })}
          {activeSessionId ? (
            <button
              type="button"
              className={cn(
                'inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md transition-colors',
                isLauncherActive
                  ? 'bg-surface-muted text-text-primary'
                  : 'text-text-muted hover:bg-surface-muted hover:text-text-primary'
              )}
              onClick={() => openLauncher(activeSessionId)}
              aria-label="打开工作区启动页"
              title="打开工作区启动页（Review / 文件 / 插件）"
            >
              <Icon name="plus" size={14} />
            </button>
          ) : null}
        </div>

        <div className="flex shrink-0 items-center gap-0.5">
          {activeSessionId ? (
            <IconButton
              icon="diff"
              label="Review"
              title="打开 Diff Review"
              onClick={() => void openDiff(activeSessionId)}
              className="h-7 w-7"
            />
          ) : null}
          <IconButton
            icon={dockMaximized ? 'minimize' : 'maximize'}
            label={dockMaximized ? '还原工作区面板' : '最大化工作区面板'}
            title={dockMaximized ? '还原面板' : '最大化面板'}
            onClick={toggleDockMaximized}
            className="h-7 w-7"
          />
          <IconButton
            icon="close"
            label="关闭工作区面板"
            title="关闭工作区面板 (Ctrl+\)"
            onClick={() => setDockOpen(false)}
            className="h-7 w-7"
          />
        </div>
      </div>

      <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
        {activeTab ? (
          renderDockTab(activeTab, activeSessionId, workingDir)
        ) : (
          <WorkspaceDockLauncher sessionId={activeSessionId} />
        )}
      </div>
    </aside>
  )
}
