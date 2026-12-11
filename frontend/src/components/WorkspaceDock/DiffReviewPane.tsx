import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { MergeView, unifiedMergeView } from '@codemirror/merge'
import { EditorState } from '@codemirror/state'
import { EditorView, lineNumbers } from '@codemirror/view'
import type { WorkspaceFileChangeDto } from '../../services/generated'
import {
  selectSessionChanges,
  selectSessionChangesError,
  selectSessionChangesLoading,
  selectSessionDiffsByPath,
  selectSessionSelectedDiffPath,
  useWorkspaceStore,
  WORKSPACE_CHANGE_STATUS_BADGE,
  type WorkspaceDiffDoc,
} from '../../store/workspace'
import { cn, toggleSetItem } from '../../lib/utils'
import { splitWorkspacePath } from '../../lib/workspacePaths'
import { FileTypeBadge } from '../ui/FileTypeBadge'
import { Icon, IconButton } from '../ui'
import {
  astrcodeEditorTheme,
  astrcodeSyntaxHighlighting,
  languageExtensionForPath,
} from './codemirrorTheme'

interface ReviewFileCardProps {
  file: WorkspaceFileChangeDto
  diffDoc?: WorkspaceDiffDoc
  mode: 'unified' | 'split'
  collapsed: boolean
  active: boolean
  feedRoot: HTMLDivElement | null
  registerCardRef: (path: string, el: HTMLElement | null) => void
  onToggleCollapse: (path: string) => void
  onLoadDiff: (path: string, force?: boolean) => void
  onOpenSource: (path: string) => void
}

const ReviewFileCard = memo(function ReviewFileCard({
  file,
  diffDoc,
  mode,
  collapsed,
  active,
  feedRoot,
  registerCardRef,
  onToggleCollapse,
  onLoadDiff,
  onOpenSource,
}: ReviewFileCardProps) {
  const cardRef = useRef<HTMLElement | null>(null)
  const editorContainerRef = useRef<HTMLDivElement>(null)
  const diff = diffDoc?.diff ?? null
  const { name, dir } = splitWorkspacePath(file.path)

  const setRefs = useCallback(
    (el: HTMLElement | null) => {
      cardRef.current = el
      registerCardRef(file.path, el)
    },
    [file.path, registerCardRef]
  )

  // Lazily fetch this file's diff once the card scrolls near the Review viewport.
  useEffect(() => {
    if (collapsed || diffDoc?.diff || diffDoc?.loading || diffDoc?.error) {
      return
    }
    const el = cardRef.current
    if (!el) return
    if (typeof IntersectionObserver === 'undefined') {
      onLoadDiff(file.path)
      return
    }
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          onLoadDiff(file.path)
          observer.disconnect()
        }
      },
      { root: feedRoot, rootMargin: '280px 0px' }
    )
    observer.observe(el)
    return () => observer.disconnect()
  }, [
    collapsed,
    diffDoc?.diff,
    diffDoc?.error,
    diffDoc?.loading,
    feedRoot,
    file.path,
    onLoadDiff,
  ])

  useEffect(() => {
    const container = editorContainerRef.current
    if (collapsed || !container || !diff || diff.isBinary) return
    if (
      (diff.truncated && !diff.originalContent && !diff.modifiedContent) ||
      (diff.source === 'session' && !diff.originalContent && diff.unifiedDiff)
    ) {
      return
    }
    container.innerHTML = ''

    const commonExtensions = [
      lineNumbers(),
      astrcodeEditorTheme,
      astrcodeSyntaxHighlighting,
      EditorState.readOnly.of(true),
      EditorView.editable.of(false),
      ...languageExtensionForPath(diff.path),
    ]

    if (mode === 'split') {
      const mergeView = new MergeView({
        a: {
          doc: diff.originalContent,
          extensions: commonExtensions,
        },
        b: {
          doc: diff.modifiedContent,
          extensions: commonExtensions,
        },
        parent: container,
        collapseUnchanged: { margin: 3, minSize: 4 },
      })
      const aScroller = mergeView.a.scrollDOM
      const bScroller = mergeView.b.scrollDOM
      let syncing = false
      let syncRafId: number | null = null
      const syncScroll = (source: HTMLElement, target: HTMLElement) => {
        if (syncing) return
        syncing = true
        target.scrollTop = source.scrollTop
        if (syncRafId !== null) {
          window.cancelAnimationFrame(syncRafId)
        }
        syncRafId = window.requestAnimationFrame(() => {
          syncRafId = null
          syncing = false
        })
      }
      const onAScroll = () => syncScroll(aScroller, bScroller)
      const onBScroll = () => syncScroll(bScroller, aScroller)
      aScroller.addEventListener('scroll', onAScroll, { passive: true })
      bScroller.addEventListener('scroll', onBScroll, { passive: true })
      return () => {
        if (syncRafId !== null) {
          window.cancelAnimationFrame(syncRafId)
          syncRafId = null
        }
        aScroller.removeEventListener('scroll', onAScroll)
        bScroller.removeEventListener('scroll', onBScroll)
        mergeView.destroy()
      }
    }

    const view = new EditorView({
      state: EditorState.create({
        doc: diff.modifiedContent,
        extensions: [
          ...commonExtensions,
          unifiedMergeView({
            original: diff.originalContent,
            mergeControls: false,
            highlightChanges: true,
            gutter: true,
            collapseUnchanged: { margin: 3, minSize: 4 },
          }),
        ],
      }),
      parent: container,
    })
    return () => {
      view.destroy()
    }
  }, [collapsed, diff, mode])

  return (
    <section
      ref={setRefs}
      data-review-path={file.path}
      className={cn(
        'overflow-hidden rounded-lg border bg-editor-bg transition-colors',
        active ? 'border-border-strong' : 'border-border'
      )}
    >
      {/* 文件 Diff 卡片标题栏 */}
      <div className="flex h-8 items-center justify-between gap-2 border-b border-border/80 bg-surface-soft/85 px-2.5 text-[12px]">
        <button
          type="button"
          className="flex min-w-0 flex-1 items-center gap-1.5 text-left outline-none"
          onClick={() => onToggleCollapse(file.path)}
          title={file.path}
        >
          <FileTypeBadge path={file.path} />
          <span className="truncate font-mono font-medium text-text-primary">
            {name}
          </span>
          {dir ? (
            <span className="hidden min-w-0 truncate font-mono text-[11px] text-text-muted/80 sm:inline">
              {dir}
            </span>
          ) : null}
        </button>

        <div className="flex shrink-0 items-center gap-2">
          {file.isBinary ? (
            <span className="font-mono text-[11px] text-text-muted">
              binary
            </span>
          ) : (
            <span className="font-mono text-[11.5px] tabular-nums">
              {file.insertions > 0 ? (
                <span className="text-success">+{file.insertions}</span>
              ) : null}
              {file.insertions > 0 && file.deletions > 0 ? ' ' : null}
              {file.deletions > 0 ? (
                <span className="text-danger">-{file.deletions}</span>
              ) : null}
            </span>
          )}
          {file.status !== 'deleted' ? (
            <button
              type="button"
              className="rounded px-1.5 py-0.5 text-[11px] text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
              onClick={() => onOpenSource(file.path)}
              title={`在编辑器打开 ${file.path}`}
            >
              源码
            </button>
          ) : null}
          <button
            type="button"
            className="inline-flex h-5 w-5 items-center justify-center rounded text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
            onClick={() => onToggleCollapse(file.path)}
            aria-expanded={!collapsed}
            aria-label={collapsed ? `展开 ${file.path}` : `折叠 ${file.path}`}
          >
            <Icon
              name="chevron-right"
              size={12}
              className={cn(
                'transition-transform duration-150',
                !collapsed && 'rotate-90'
              )}
            />
          </button>
        </div>
      </div>

      {/* Diff 内容 */}
      {!collapsed ? (
        diffDoc?.error ? (
          <div className="flex items-center justify-between gap-2 px-3 py-3 text-[12px] text-danger">
            <span className="min-w-0 truncate">{diffDoc.error}</span>
            <button
              type="button"
              className="shrink-0 rounded border border-border px-2 py-0.5 text-[11px] text-text-secondary hover:bg-surface-muted hover:text-text-primary"
              onClick={() => onLoadDiff(file.path, true)}
            >
              重试
            </button>
          </div>
        ) : !diff ? (
          <div className="px-3 py-4 text-[12px] text-text-muted">
            {diffDoc?.loading ? `正在加载 ${name} 变更…` : '等待加载变更…'}
          </div>
        ) : diff.isBinary ? (
          <div className="px-3 py-3 text-[12px] text-text-muted">
            二进制文件不支持文本 Diff 对比
          </div>
        ) : (diff.truncated &&
            !diff.originalContent &&
            !diff.modifiedContent &&
            diff.unifiedDiff) ||
          (diff.source === 'session' &&
            !diff.originalContent &&
            diff.unifiedDiff) ? (
          <div>
            {diff.truncated ? (
              <div className="border-b border-border/60 bg-warning-soft/30 px-3 py-1.5 text-[11.5px] text-warning">
                变更内容超过单次预览上限，已截断并仅展示 Unified Diff
              </div>
            ) : null}
            <pre className="m-0 overflow-x-auto p-3 font-mono text-[12px] leading-relaxed text-code-text">
              {diff.unifiedDiff}
            </pre>
          </div>
        ) : diff.truncated && !diff.originalContent && !diff.modifiedContent ? (
          <div className="px-3 py-3 text-[12px] text-text-muted">
            变更内容过大，已跳过内联对比预览
          </div>
        ) : (
          <div
            ref={editorContainerRef}
            className={cn(
              'review-diff-host min-w-0',
              mode === 'split' ? 'review-split-host' : 'review-unified-host'
            )}
          />
        )
      ) : null}
    </section>
  )
})

interface DiffReviewPaneProps {
  sessionId: string
}

export function DiffReviewPane({ sessionId }: DiffReviewPaneProps) {
  const changes = useWorkspaceStore((state) =>
    selectSessionChanges(state, sessionId)
  )
  const changesLoading = useWorkspaceStore((state) =>
    selectSessionChangesLoading(state, sessionId)
  )
  const changesError = useWorkspaceStore((state) =>
    selectSessionChangesError(state, sessionId)
  )
  const selectedDiffPath = useWorkspaceStore((state) =>
    selectSessionSelectedDiffPath(state, sessionId)
  )
  const diffsByPath = useWorkspaceStore((state) =>
    selectSessionDiffsByPath(state, sessionId)
  )
  const refreshChanges = useWorkspaceStore((s) => s.refreshChanges)
  const selectDiffFile = useWorkspaceStore((s) => s.selectDiffFile)
  const loadFileDiff = useWorkspaceStore((s) => s.loadFileDiff)
  const openFile = useWorkspaceStore((s) => s.openFile)

  const [mode, setMode] = useState<'unified' | 'split'>('unified')
  const [railOpen, setRailOpen] = useState(true)
  const [filterOpen, setFilterOpen] = useState(false)
  const [filterQuery, setFilterQuery] = useState('')
  const [collapsedPaths, setCollapsedPaths] = useState<Set<string>>(
    () => new Set()
  )
  const [feedRoot, setFeedRoot] = useState<HTMLDivElement | null>(null)
  const cardRefs = useRef<Map<string, HTMLElement>>(new Map())
  const mountedRef = useRef(true)
  const refreshGenerationRef = useRef(0)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      refreshGenerationRef.current += 1
    }
  }, [sessionId])

  const files = useMemo(() => changes?.files ?? [], [changes?.files])
  const trimmedFilter = filterQuery.trim().toLowerCase()
  const filteredFiles = useMemo(
    () =>
      trimmedFilter
        ? files.filter((file) =>
            file.path.toLowerCase().includes(trimmedFilter)
          )
        : files,
    [files, trimmedFilter]
  )
  const selectedPath = selectedDiffPath ?? filteredFiles[0]?.path ?? null

  useEffect(() => {
    if (!changes && !changesLoading && !changesError) {
      void refreshChanges(sessionId)
    }
  }, [refreshChanges, sessionId, changes, changesLoading, changesError])

  // When a specific file is requested (e.g. from ChangedFilesBar or FileChip),
  // scroll directly to its card once rendered.
  useEffect(() => {
    if (!selectedDiffPath) return
    const target = cardRefs.current.get(selectedDiffPath)
    if (target) {
      target.scrollIntoView({ behavior: 'smooth', block: 'start' })
    }
  }, [selectedDiffPath])

  const registerCardRef = useCallback(
    (path: string, el: HTMLElement | null) => {
      if (el) {
        cardRefs.current.set(path, el)
      } else {
        cardRefs.current.delete(path)
      }
    },
    []
  )

  const handleToggleCollapse = useCallback((path: string) => {
    setCollapsedPaths((prev) => toggleSetItem(prev, path))
  }, [])

  const handleLoadDiff = useCallback(
    (path: string, force?: boolean) => {
      void loadFileDiff(sessionId, path, force)
    },
    [loadFileDiff, sessionId]
  )

  const handleOpenSource = useCallback(
    (path: string) => {
      void openFile(sessionId, path)
    },
    [openFile, sessionId]
  )

  const handleJumpToFile = useCallback(
    (path: string) => {
      setCollapsedPaths((prev) => {
        if (!prev.has(path)) return prev
        const next = new Set(prev)
        next.delete(path)
        return next
      })
      void selectDiffFile(sessionId, path)
      const target = cardRefs.current.get(path)
      if (target) {
        target.scrollIntoView({ behavior: 'smooth', block: 'start' })
      }
    },
    [selectDiffFile, sessionId]
  )

  const handleRefreshAll = useCallback(() => {
    const generation = ++refreshGenerationRef.current
    void refreshChanges(sessionId)
    const pathsToRefresh = filteredFiles
      .filter((file) => Boolean(diffsByPath[file.path]))
      .map((file) => file.path)
    if (pathsToRefresh.length === 0) return

    const concurrency = Math.min(6, pathsToRefresh.length)
    let index = 0
    const runWorker = async () => {
      while (index < pathsToRefresh.length) {
        if (
          !mountedRef.current ||
          refreshGenerationRef.current !== generation
        ) {
          return
        }
        const nextPath = pathsToRefresh[index]
        index += 1
        await loadFileDiff(sessionId, nextPath, true)
      }
    }
    for (let i = 0; i < concurrency; i += 1) {
      void runWorker()
    }
  }, [filteredFiles, loadFileDiff, refreshChanges, sessionId, diffsByPath])

  const sourceLabel = changes?.source === 'session' ? 'Session' : 'Uncommitted'

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden bg-editor-bg">
      {/* 顶部极简摘要与操作条 */}
      <div className="flex h-9 shrink-0 items-center justify-between gap-2 border-b border-border bg-panel-bg/80 px-3 text-[12px]">
        <div className="flex min-w-0 items-center gap-2.5">
          <span className="rounded-md border border-border bg-surface-soft px-2 py-0.5 text-[11.5px] font-medium text-text-primary">
            {sourceLabel}
          </span>
          {changes ? (
            <span className="font-mono text-[12px] tabular-nums">
              <span className="text-success">+{changes.totalInsertions}</span>{' '}
              <span className="text-danger">-{changes.totalDeletions}</span>
            </span>
          ) : null}
          {changes?.truncated ? (
            <span
              className="rounded bg-warning-soft/40 px-1.5 py-0.5 text-[11px] text-warning"
              title="变更文件超过单次展示上限，已截断"
            >
              已截断
            </span>
          ) : null}
          {filterOpen ? (
            <input
              type="text"
              value={filterQuery}
              onChange={(event) => setFilterQuery(event.target.value)}
              placeholder="筛选文件路径…"
              autoFocus
              className="h-6 w-[150px] rounded-md border border-border bg-surface-soft px-2 text-[11.5px] text-text-primary placeholder:text-text-muted outline-none focus:border-border-strong"
            />
          ) : null}
        </div>

        <div className="flex shrink-0 items-center gap-1">
          <div className="inline-flex overflow-hidden rounded-md border border-border text-[11px]">
            <button
              type="button"
              className={cn(
                'px-2 py-0.5 transition-colors',
                mode === 'unified'
                  ? 'bg-surface-muted font-medium text-text-primary'
                  : 'text-text-muted hover:text-text-primary'
              )}
              onClick={() => setMode('unified')}
            >
              行内
            </button>
            <button
              type="button"
              className={cn(
                'px-2 py-0.5 transition-colors',
                mode === 'split'
                  ? 'bg-surface-muted font-medium text-text-primary'
                  : 'text-text-muted hover:text-text-primary'
              )}
              onClick={() => setMode('split')}
            >
              分栏
            </button>
          </div>
          <IconButton
            icon="search"
            label="筛选变更文件"
            title="筛选变更文件"
            onClick={() => {
              if (filterOpen) {
                setFilterQuery('')
                setFilterOpen(false)
              } else {
                setFilterOpen(true)
              }
            }}
            className={cn(
              'h-6 w-6',
              filterOpen && 'bg-surface-muted text-text-primary'
            )}
          />
          <IconButton
            icon="refresh"
            label="刷新变更"
            title="刷新变更"
            onClick={handleRefreshAll}
            className="h-6 w-6"
          />
          <IconButton
            icon="panel-right"
            label={railOpen ? '隐藏文件目录' : '显示文件目录'}
            title={railOpen ? '隐藏右侧变更文件栏' : '显示右侧变更文件栏'}
            onClick={() => setRailOpen((open) => !open)}
            className={cn(
              'h-6 w-6',
              railOpen && 'bg-surface-muted text-text-primary'
            )}
          />
        </div>
      </div>

      {/* 主体：左流式 Diff 卡片 + 右窄变更文件栏 */}
      {changesLoading && files.length === 0 ? (
        <div className="flex flex-1 items-center justify-center text-[12.5px] text-text-muted">
          正在检查工作区变更…
        </div>
      ) : changesError && files.length === 0 ? (
        <div className="flex flex-1 flex-col items-center justify-center gap-2 px-4 text-center text-[12.5px]">
          <span className="text-danger">{changesError}</span>
          <button
            type="button"
            className="rounded-md border border-border px-2.5 py-1 text-[12px] text-text-secondary transition-colors hover:bg-surface-muted hover:text-text-primary"
            onClick={() => void refreshChanges(sessionId)}
          >
            重试
          </button>
        </div>
      ) : files.length === 0 ? (
        <div className="flex flex-1 items-center justify-center text-[12.5px] text-text-muted">
          当前工作区暂无未提交变更
        </div>
      ) : (
        <div className="flex min-h-0 flex-1 overflow-hidden">
          {/* 左侧流式多文件 Diff 主栏 */}
          <div
            ref={setFeedRoot}
            className="min-h-0 min-w-0 flex-1 space-y-3 overflow-y-auto px-3 py-2.5"
          >
            {filteredFiles.length === 0 ? (
              <div className="py-10 text-center text-[12.5px] text-text-muted">
                没有匹配 “{filterQuery}” 的变更文件
              </div>
            ) : (
              filteredFiles.map((file) => (
                <ReviewFileCard
                  key={file.path}
                  file={file}
                  diffDoc={diffsByPath[file.path]}
                  mode={mode}
                  collapsed={collapsedPaths.has(file.path)}
                  active={file.path === selectedPath}
                  feedRoot={feedRoot}
                  registerCardRef={registerCardRef}
                  onToggleCollapse={handleToggleCollapse}
                  onLoadDiff={handleLoadDiff}
                  onOpenSource={handleOpenSource}
                />
              ))
            )}
          </div>

          {/* 右侧窄变更文件栏（Antigravity Changes Rail） */}
          {railOpen ? (
            <aside
              aria-label="变更文件列表"
              className="flex w-[184px] shrink-0 flex-col overflow-hidden border-l border-border bg-sidebar-bg/45"
            >
              <div className="flex h-7 shrink-0 items-center justify-between px-2.5 text-[11px] font-medium text-text-muted">
                <span>Changes</span>
                <span className="font-mono tabular-nums">
                  {filteredFiles.length}
                </span>
              </div>
              <div className="min-h-0 flex-1 space-y-px overflow-y-auto px-1.5 pb-3">
                {filteredFiles.map((file) => {
                  const badge = WORKSPACE_CHANGE_STATUS_BADGE[file.status] ?? {
                    label: 'M',
                    color: 'text-text-muted',
                  }
                  const active = file.path === selectedPath
                  const { name, dir } = splitWorkspacePath(file.path)
                  return (
                    <button
                      key={file.path}
                      type="button"
                      className={cn(
                        'flex h-7 w-full items-center gap-1.5 rounded-md px-1.5 text-left text-[12px] transition-colors',
                        active
                          ? 'bg-surface-muted font-medium text-text-primary'
                          : 'text-text-secondary hover:bg-surface-muted/65 hover:text-text-primary'
                      )}
                      onClick={() => handleJumpToFile(file.path)}
                      title={file.path}
                    >
                      <FileTypeBadge path={file.path} />
                      <span className="min-w-0 flex-1 truncate">{name}</span>
                      {dir ? (
                        <span className="max-w-[44px] shrink-0 truncate font-mono text-[10px] text-text-muted/65">
                          {dir.split('/').pop()}
                        </span>
                      ) : null}
                      <span
                        className={cn(
                          'w-3 shrink-0 text-right font-mono text-[11px] font-bold',
                          badge.color
                        )}
                      >
                        {badge.label}
                      </span>
                    </button>
                  )
                })}
              </div>
            </aside>
          ) : null}
        </div>
      )}
    </div>
  )
}
