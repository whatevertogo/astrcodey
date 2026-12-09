import { useState } from 'react'
import { cn } from '../../lib/utils'
import { useAppStore } from '../../store/conversation'
import { useNavigationStore } from '../../store/navigation'
import {
  selectSessionWorkspace,
  useWorkspaceStore,
} from '../../store/workspace'
import { FileTypeBadge } from '../ui/FileTypeBadge'
import { Icon, IconButton } from '../ui'
import { ensureBuiltinDockProviders } from './builtinDockProviders'
import { getDockProvider, type DockTab } from './dockRegistry'
import { FileQuickPicker } from './FileQuickPicker'

ensureBuiltinDockProviders()

function TabIcon({ tab }: { tab: DockTab }) {
  if (tab.kind === 'file') {
    return <FileTypeBadge path={tab.path} />
  }
  if (tab.kind === 'diff') {
    return <Icon name="diff" size={13} className="shrink-0 text-accent" />
  }
  return <Icon name="plug" size={13} className="shrink-0 text-text-muted" />
}

export default function WorkspaceDock() {
  const activeSessionId = useAppStore((s) => s.activeSessionId)
  const workingDir = useAppStore((s) => s.workingDir)
  const dockMaximized = useNavigationStore((s) => s.dockMaximized)
  const toggleDockMaximized = useNavigationStore((s) => s.toggleDockMaximized)
  const setDockOpen = useNavigationStore((s) => s.setDockOpen)

  const sessionWorkspace = useWorkspaceStore((state) =>
    selectSessionWorkspace(state, activeSessionId)
  )
  const selectTab = useWorkspaceStore((s) => s.selectTab)
  const closeTab = useWorkspaceStore((s) => s.closeTab)
  const openFile = useWorkspaceStore((s) => s.openFile)
  const openDiff = useWorkspaceStore((s) => s.openDiff)

  const [pickerOpen, setPickerOpen] = useState(false)

  const tabs = sessionWorkspace.tabs
  const activeTab =
    tabs.find((tab) => tab.id === sessionWorkspace.activeTabId) ??
    tabs[0] ??
    null
  const provider = activeTab ? getDockProvider(activeTab) : undefined

  return (
    <aside
      aria-label="工作区面板"
      className="flex h-full min-h-0 min-w-0 flex-1 flex-col overflow-hidden bg-editor-bg text-text-primary"
    >
      <div className="flex h-10 shrink-0 items-center justify-between gap-2 border-b border-border bg-sidebar-bg/70 px-2">
        <div className="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto">
          {tabs.map((tab) => {
            const isActive = activeTab?.id === tab.id
            return (
              <div
                key={tab.id}
                className={cn(
                  'group flex h-7 max-w-[200px] shrink-0 items-center gap-1.5 rounded-md border px-2 text-[12px] transition-colors',
                  isActive
                    ? 'border-border-strong bg-editor-bg text-text-primary'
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
              className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
              onClick={() => setPickerOpen(true)}
              aria-label="打开文件"
              title="打开工作区文件"
            >
              <Icon name="plus" size={14} />
            </button>
          ) : null}
        </div>

        <div className="flex shrink-0 items-center gap-0.5">
          {activeSessionId ? (
            <IconButton
              icon="diff"
              label="查看变更"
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
        {activeTab && provider ? (
          provider.render({
            tab: activeTab,
            sessionId: activeSessionId,
            workingDir,
          })
        ) : (
          <div className="flex min-h-0 flex-1 flex-col items-center justify-center px-6 text-center">
            <span className="mb-3 inline-flex h-10 w-10 items-center justify-center rounded-xl border border-border bg-surface-soft text-text-muted">
              <Icon name="panel-right" size={18} />
            </span>
            <p className="text-[13px] font-medium text-text-primary">
              工作区面板就绪
            </p>
            <p className="mt-1.5 max-w-[280px] text-[12px] leading-relaxed text-text-muted">
              点击对话中的文件路径、Diff Review，或点上方 + 打开工作区文件。
            </p>
            {activeSessionId ? (
              <div className="mt-4 flex items-center gap-2">
                <button
                  type="button"
                  className="rounded-lg border border-border bg-surface px-3 py-1.5 text-[12px] font-medium text-text-primary transition-colors hover:bg-surface-muted"
                  onClick={() => setPickerOpen(true)}
                >
                  打开文件
                </button>
                <button
                  type="button"
                  className="rounded-lg border border-border bg-surface-soft px-3 py-1.5 text-[12px] text-text-secondary transition-colors hover:bg-surface-muted hover:text-text-primary"
                  onClick={() => void openDiff(activeSessionId)}
                >
                  查看变更
                </button>
              </div>
            ) : null}
          </div>
        )}
      </div>

      {activeSessionId ? (
        <FileQuickPicker
          sessionId={activeSessionId}
          open={pickerOpen}
          onClose={() => setPickerOpen(false)}
          onSelectFile={(path) => void openFile(activeSessionId, path)}
        />
      ) : null}
    </aside>
  )
}
