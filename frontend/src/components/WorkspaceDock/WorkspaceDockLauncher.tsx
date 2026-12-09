import { useEffect, useMemo, useRef, useState } from 'react'
import * as api from '../../services/api'
import type { WorkspaceSearchItemDto } from '../../services/generated'
import type {
  AgentSessionStatus,
  ExtensionStateView,
  WorkbenchViewInfo,
} from '../../services/types'
import { useAppStore } from '../../store/conversation'
import { useNavigationStore } from '../../store/navigation'
import {
  selectSessionWorkspace,
  useWorkspaceStore,
} from '../../store/workspace'
import { cn } from '../../lib/utils'
import { FileTypeBadge } from '../ui/FileTypeBadge'
import { Icon } from '../ui/Icon'
import { resolveWorkbenchIcon } from '../Workbench/resolveWorkbenchIcon'

interface ExtensionViewEntry {
  extension: ExtensionStateView
  view: WorkbenchViewInfo
}

function agentStatusClass(status: AgentSessionStatus): string {
  switch (status) {
    case 'running':
      return 'text-accent'
    case 'completed':
      return 'text-success'
    case 'failed':
      return 'text-danger'
  }
}

export function WorkspaceDockLauncher({
  sessionId,
}: {
  sessionId: string | null
}) {
  const extensions = useAppStore((s) => s.extensions)
  const agentSessions = useAppStore((s) => s.agentSessions)
  const switchSession = useAppStore((s) => s.switchSession)
  const navigate = useNavigationStore((s) => s.navigate)

  const workspace = useWorkspaceStore((state) =>
    selectSessionWorkspace(state, sessionId)
  )
  const openFile = useWorkspaceStore((s) => s.openFile)
  const openDiff = useWorkspaceStore((s) => s.openDiff)
  const openExtensionDockTab = useWorkspaceStore((s) => s.openExtensionDockTab)

  const [query, setQuery] = useState('')
  const [fileBrowserOpen, setFileBrowserOpen] = useState(false)
  const [pluginsExpanded, setPluginsExpanded] = useState(false)
  const [files, setFiles] = useState<WorkspaceSearchItemDto[]>([])
  const [filesLoading, setFilesLoading] = useState(false)
  const [selectedFileIndex, setSelectedFileIndex] = useState(0)
  const inputRef = useRef<HTMLInputElement>(null)

  const trimmedQuery = query.trim()
  const showFileResults = Boolean(
    sessionId && (trimmedQuery || fileBrowserOpen)
  )

  useEffect(() => {
    if (!sessionId || !showFileResults) return
    let cancelled = false
    const timer = window.setTimeout(() => {
      setFilesLoading(true)
      api
        .searchWorkspaceFiles(sessionId, trimmedQuery, 24)
        .then((res) => {
          if (cancelled) return
          setFiles(res.items)
          setSelectedFileIndex(0)
        })
        .catch(() => {
          if (!cancelled) setFiles([])
        })
        .finally(() => {
          if (!cancelled) setFilesLoading(false)
        })
    }, 100)
    return () => {
      cancelled = true
      window.clearTimeout(timer)
    }
  }, [sessionId, showFileResults, trimmedQuery])

  const allWorkbenchViews = useMemo<ExtensionViewEntry[]>(() => {
    const entries: ExtensionViewEntry[] = []
    for (const extension of extensions) {
      if (!extension.enabled || !extension.loaded) continue
      for (const view of extension.declaration?.workbenchViews ?? []) {
        entries.push({ extension, view })
      }
    }
    entries.sort(
      (a, b) =>
        a.view.order - b.view.order ||
        a.extension.extensionId.localeCompare(b.extension.extensionId) ||
        a.view.id.localeCompare(b.view.id)
    )
    return entries
  }, [extensions])

  // Plugin views explicitly declaring `placement: 'dock_tab'` (e.g. astrcode-mode Implementation Plan)
  // are surfaced directly in the Dock Artifacts / Panels section without frontend hardcoding.
  const dockTabViews = useMemo(
    () => allWorkbenchViews.filter(({ view }) => view.placement === 'dock_tab'),
    [allWorkbenchViews]
  )
  const otherPluginViews = useMemo(
    () => allWorkbenchViews.filter(({ view }) => view.placement !== 'dock_tab'),
    [allWorkbenchViews]
  )

  const lowerQuery = trimmedQuery.toLowerCase()
  const matchesFilter = (text: string) =>
    !lowerQuery || text.toLowerCase().includes(lowerQuery)

  const filteredDockViews = useMemo(
    () =>
      dockTabViews.filter(
        ({ extension, view }) =>
          matchesFilter(view.title) || matchesFilter(extension.extensionId)
      ),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [dockTabViews, lowerQuery]
  )
  const filteredPluginViews = useMemo(
    () =>
      otherPluginViews.filter(
        ({ extension, view }) =>
          matchesFilter(view.title) || matchesFilter(extension.extensionId)
      ),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [otherPluginViews, lowerQuery]
  )

  const changedFileCount = workspace.changes?.files.length ?? 0
  const totalInsertions = workspace.changes?.totalInsertions ?? 0
  const totalDeletions = workspace.changes?.totalDeletions ?? 0

  const handleOpenExtensionInDock = (entry: ExtensionViewEntry) => {
    if (sessionId) {
      openExtensionDockTab(
        sessionId,
        entry.extension.extensionId,
        entry.view.id,
        entry.view.title,
        entry.view.icon
      )
    } else {
      navigate(
        {
          kind: 'extension',
          extensionId: entry.extension.extensionId,
          viewId: entry.view.id,
        },
        null
      )
    }
  }

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-y-auto bg-editor-bg px-5 py-4 text-text-primary">
      {/* 顶部胶囊搜索框 */}
      <div className="relative mb-4">
        <Icon
          name="search"
          size={14}
          className="pointer-events-none absolute top-1/2 left-3.5 -translate-y-1/2 text-text-muted"
        />
        <input
          ref={inputRef}
          type="text"
          value={query}
          onChange={(event) => {
            setQuery(event.target.value)
            if (event.target.value.trim()) {
              setFileBrowserOpen(true)
            }
          }}
          onKeyDown={(event) => {
            if (!showFileResults || files.length === 0) return
            if (event.key === 'ArrowDown') {
              event.preventDefault()
              setSelectedFileIndex((prev) => (prev + 1) % files.length)
            } else if (event.key === 'ArrowUp') {
              event.preventDefault()
              setSelectedFileIndex(
                (prev) => (prev - 1 + files.length) % files.length
              )
            } else if (event.key === 'Enter' && sessionId) {
              const target = files[selectedFileIndex]
              if (target) {
                event.preventDefault()
                void openFile(sessionId, target.path)
              }
            } else if (event.key === 'Escape') {
              setQuery('')
              setFileBrowserOpen(false)
            }
          }}
          placeholder="Search files, Review, or plugins…"
          className="h-9 w-full rounded-full border border-border-strong/70 bg-surface-soft/80 pr-8 pl-9 text-[13px] text-text-primary placeholder:text-text-muted outline-none transition-colors focus:border-link/60 focus:bg-surface"
        />
        {query ? (
          <button
            type="button"
            className="absolute top-1/2 right-2.5 inline-flex h-5 w-5 -translate-y-1/2 items-center justify-center rounded-full text-text-muted hover:bg-surface-muted hover:text-text-primary"
            onClick={() => {
              setQuery('')
              setFileBrowserOpen(false)
              inputRef.current?.focus()
            }}
            aria-label="清空搜索"
          >
            <Icon name="close" size={11} />
          </button>
        ) : null}
      </div>

      {/* 主操作列表（先做 Review + Open File + Plugins） */}
      <div className="space-y-0.5">
        {sessionId && matchesFilter('review diff changes 变更 审查') ? (
          <button
            type="button"
            className="flex h-9 w-full items-center justify-between gap-2 rounded-lg px-2.5 text-left text-[13px] text-text-secondary transition-colors hover:bg-surface-muted/80 hover:text-text-primary"
            onClick={() => void openDiff(sessionId)}
          >
            <span className="flex min-w-0 items-center gap-2.5">
              <Icon
                name="diff"
                size={15}
                className="shrink-0 text-text-muted"
              />
              <span className="font-medium text-text-primary">Review</span>
            </span>
            {changedFileCount > 0 ? (
              <span className="flex shrink-0 items-center gap-1.5 font-mono text-[11.5px] tabular-nums">
                <span className="text-text-muted">
                  {changedFileCount} {changedFileCount === 1 ? 'file' : 'files'}
                </span>
                {totalInsertions > 0 ? (
                  <span className="text-success">+{totalInsertions}</span>
                ) : null}
                {totalDeletions > 0 ? (
                  <span className="text-danger">-{totalDeletions}</span>
                ) : null}
              </span>
            ) : null}
          </button>
        ) : null}

        {sessionId && matchesFilter('open file 打开文件 源码') ? (
          <button
            type="button"
            className={cn(
              'flex h-9 w-full items-center justify-between gap-2 rounded-lg px-2.5 text-left text-[13px] transition-colors',
              fileBrowserOpen
                ? 'bg-surface-muted/70 text-text-primary'
                : 'text-text-secondary hover:bg-surface-muted/80 hover:text-text-primary'
            )}
            onClick={() => {
              setFileBrowserOpen((open) => !open)
              inputRef.current?.focus()
            }}
          >
            <span className="flex min-w-0 items-center gap-2.5">
              <Icon
                name="file-text"
                size={15}
                className="shrink-0 text-text-muted"
              />
              <span>Open File</span>
            </span>
            <Icon
              name="chevron-right"
              size={13}
              className={cn(
                'shrink-0 text-text-muted transition-transform duration-150',
                fileBrowserOpen && 'rotate-90'
              )}
            />
          </button>
        ) : null}

        {matchesFilter('plugins 插件 扩展') ||
        filteredPluginViews.length > 0 ? (
          <div>
            <button
              type="button"
              className="flex h-9 w-full items-center justify-between gap-2 rounded-lg px-2.5 text-left text-[13px] text-text-secondary transition-colors hover:bg-surface-muted/80 hover:text-text-primary"
              onClick={() => setPluginsExpanded((open) => !open)}
              aria-expanded={pluginsExpanded || Boolean(lowerQuery)}
            >
              <span className="flex min-w-0 items-center gap-2.5">
                <Icon
                  name="plug"
                  size={15}
                  className="shrink-0 text-text-muted"
                />
                <span>Plugins</span>
              </span>
              <span className="flex shrink-0 items-center gap-1.5 text-[11.5px] text-text-muted">
                {otherPluginViews.length > 0 ? (
                  <span className="font-mono tabular-nums">
                    {otherPluginViews.length}
                  </span>
                ) : null}
                <Icon
                  name="chevron-right"
                  size={13}
                  className={cn(
                    'transition-transform duration-150',
                    (pluginsExpanded || Boolean(lowerQuery)) && 'rotate-90'
                  )}
                />
              </span>
            </button>

            {(pluginsExpanded ||
              (Boolean(lowerQuery) && filteredPluginViews.length > 0)) && (
              <div className="mt-0.5 space-y-0.5 pl-6">
                {filteredPluginViews.map((entry) => (
                  <button
                    key={`${entry.extension.extensionId}:${entry.view.id}`}
                    type="button"
                    className="flex h-8 w-full items-center justify-between gap-2 rounded-md px-2 text-left text-[12.5px] text-text-secondary transition-colors hover:bg-surface-muted/70 hover:text-text-primary"
                    onClick={() => handleOpenExtensionInDock(entry)}
                  >
                    <span className="flex min-w-0 items-center gap-2">
                      <Icon
                        name={resolveWorkbenchIcon(entry.view.icon)}
                        size={13}
                        className="shrink-0 opacity-80"
                      />
                      <span className="truncate">{entry.view.title}</span>
                    </span>
                    <span className="shrink-0 font-mono text-[10.5px] text-text-muted">
                      {entry.extension.extensionId}
                    </span>
                  </button>
                ))}
                <button
                  type="button"
                  className="flex h-7 w-full items-center gap-1.5 rounded-md px-2 text-left text-[11.5px] text-text-muted transition-colors hover:bg-surface-muted/60 hover:text-text-primary"
                  onClick={() => navigate({ kind: 'plugins' }, sessionId)}
                >
                  <span>管理全部插件…</span>
                </button>
              </div>
            )}
          </div>
        ) : null}
      </div>

      {/* 内联工作区文件浏览 / 搜索结果 */}
      {showFileResults && sessionId ? (
        <div className="mt-4">
          <div className="mb-1.5 flex items-center justify-between px-2.5 text-[11.5px] font-medium text-text-muted">
            <span>
              {trimmedQuery ? 'Matching Files' : 'Workspace Files'}
              {files.length > 0 ? (
                <span className="ml-1.5 font-mono tabular-nums">
                  {files.length}
                </span>
              ) : null}
            </span>
            {filesLoading ? <span>检索中…</span> : null}
          </div>
          {!filesLoading && files.length === 0 ? (
            <div className="px-2.5 py-2 text-[12px] text-text-muted">
              未找到匹配的工作区文件
            </div>
          ) : (
            <div className="max-h-[220px] space-y-px overflow-y-auto">
              {files.map((item, idx) => (
                <button
                  key={item.path}
                  type="button"
                  className={cn(
                    'flex h-8 w-full items-center gap-2 rounded-lg px-2.5 text-left text-[12.5px] transition-colors',
                    idx === selectedFileIndex
                      ? 'bg-surface-muted text-text-primary'
                      : 'text-text-secondary hover:bg-surface-muted/70 hover:text-text-primary'
                  )}
                  onMouseEnter={() => setSelectedFileIndex(idx)}
                  onClick={() => void openFile(sessionId, item.path)}
                >
                  <FileTypeBadge path={item.path} />
                  <span className="min-w-0 flex-1 truncate font-mono">
                    {item.path}
                  </span>
                </button>
              ))}
            </div>
          )}
        </div>
      ) : null}

      {/* 插件贡献的右侧栏视图（自动发现 placement === 'dock_tab'，如 astrcode-mode 的 Implementation Plan） */}
      {filteredDockViews.length > 0 ? (
        <section className="mt-5">
          <div className="mb-1.5 flex items-center gap-2 px-2.5 text-[11.5px] font-medium text-text-muted">
            <span>Artifacts</span>
            <span className="font-mono text-[11px] tabular-nums">
              {filteredDockViews.length}
            </span>
          </div>
          <div className="space-y-0.5">
            {filteredDockViews.map((entry) => (
              <button
                key={`${entry.extension.extensionId}:${entry.view.id}`}
                type="button"
                className="flex h-8 w-full items-center justify-between gap-2 rounded-lg px-2.5 text-left text-[13px] text-text-secondary transition-colors hover:bg-surface-muted/80 hover:text-text-primary"
                onClick={() => handleOpenExtensionInDock(entry)}
                title={`${entry.view.title} · ${entry.extension.extensionId}`}
              >
                <span className="flex min-w-0 items-center gap-2.5">
                  <Icon
                    name={resolveWorkbenchIcon(entry.view.icon)}
                    size={14}
                    className="shrink-0 text-text-muted"
                  />
                  <span className="truncate">{entry.view.title}</span>
                </span>
                <span className="shrink-0 font-mono text-[10.5px] text-text-muted/80">
                  {entry.extension.extensionId}
                </span>
              </button>
            ))}
          </div>
        </section>
      ) : null}

      {/* 当前会话子 Agent 列表 */}
      {agentSessions.length > 0 ? (
        <section className="mt-5">
          <div className="mb-1.5 flex items-center gap-2 px-2.5 text-[11.5px] font-medium text-text-muted">
            <span>Subagents</span>
            <span className="font-mono text-[11px] tabular-nums">
              {agentSessions.length}
            </span>
          </div>
          <div className="space-y-0.5">
            {agentSessions.map((agent) => (
              <button
                key={agent.childSessionId}
                type="button"
                className="flex min-h-8 w-full items-center gap-2.5 rounded-lg px-2.5 py-1 text-left text-[12.5px] text-text-secondary transition-colors hover:bg-surface-muted/80 hover:text-text-primary"
                onClick={() => {
                  navigate({ kind: 'chat' }, agent.childSessionId)
                  void switchSession(agent.childSessionId)
                }}
                title={agent.task}
              >
                <span
                  className={cn(
                    'text-[10px] shrink-0',
                    agentStatusClass(agent.status)
                  )}
                  aria-hidden="true"
                >
                  ●
                </span>
                <span className="min-w-0 flex-1 truncate">
                  {agent.agentName}
                </span>
              </button>
            ))}
          </div>
        </section>
      ) : null}
    </div>
  )
}
