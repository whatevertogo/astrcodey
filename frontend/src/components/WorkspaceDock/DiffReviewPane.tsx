import { useEffect, useRef, useState } from 'react'
import { MergeView, unifiedMergeView } from '@codemirror/merge'
import { EditorState } from '@codemirror/state'
import { EditorView, lineNumbers } from '@codemirror/view'
import {
  selectSessionWorkspace,
  useWorkspaceStore,
} from '../../store/workspace'
import { cn } from '../../lib/utils'
import { FileTypeBadge } from '../ui/FileTypeBadge'
import { IconButton } from '../ui'
import {
  astrcodeEditorTheme,
  astrcodeSyntaxHighlighting,
  languageExtensionForPath,
} from './codemirrorTheme'

const STATUS_BADGE: Record<string, { label: string; color: string }> = {
  added: { label: 'A', color: 'text-success' },
  untracked: { label: 'U', color: 'text-success' },
  modified: { label: 'M', color: 'text-warning' },
  deleted: { label: 'D', color: 'text-danger' },
  renamed: { label: 'R', color: 'text-link' },
}

interface DiffReviewPaneProps {
  sessionId: string
}

export function DiffReviewPane({ sessionId }: DiffReviewPaneProps) {
  const workspace = useWorkspaceStore((state) =>
    selectSessionWorkspace(state, sessionId)
  )
  const refreshChanges = useWorkspaceStore((s) => s.refreshChanges)
  const selectDiffFile = useWorkspaceStore((s) => s.selectDiffFile)
  const openFile = useWorkspaceStore((s) => s.openFile)

  const [mode, setMode] = useState<'unified' | 'split'>('unified')
  const containerRef = useRef<HTMLDivElement>(null)

  const files = workspace.changes?.files ?? []
  const selectedPath = workspace.selectedDiffPath ?? files[0]?.path ?? null
  const diffDoc = selectedPath ? workspace.diffsByPath[selectedPath] : undefined
  const diff = diffDoc?.diff ?? null

  useEffect(() => {
    if (!workspace.changes && !workspace.changesLoading) {
      void refreshChanges(sessionId)
    }
  }, [refreshChanges, sessionId, workspace.changes, workspace.changesLoading])

  useEffect(() => {
    if (selectedPath && !diffDoc) {
      void selectDiffFile(sessionId, selectedPath)
    }
  }, [diffDoc, selectDiffFile, selectedPath, sessionId])

  useEffect(() => {
    const container = containerRef.current
    if (!container || !diff || diff.isBinary) return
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
      const syncScroll = (source: HTMLElement, target: HTMLElement) => {
        if (syncing) return
        syncing = true
        target.scrollTop = source.scrollTop
        window.requestAnimationFrame(() => {
          syncing = false
        })
      }
      const onAScroll = () => syncScroll(aScroller, bScroller)
      const onBScroll = () => syncScroll(bScroller, aScroller)
      aScroller.addEventListener('scroll', onAScroll, { passive: true })
      bScroller.addEventListener('scroll', onBScroll, { passive: true })
      return () => {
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
  }, [diff, mode])

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden bg-editor-bg">
      {/* 顶部工具条 */}
      <div className="flex h-8 shrink-0 items-center justify-between gap-2 border-b border-border px-3 text-[12px]">
        <div className="flex min-w-0 items-center gap-2">
          <span className="font-medium text-text-primary">
            {files.length} files changed
          </span>
          {workspace.changes ? (
            <span className="font-mono text-[11.5px]">
              <span className="text-success">
                +{workspace.changes.totalInsertions}
              </span>{' '}
              <span className="text-danger">
                -{workspace.changes.totalDeletions}
              </span>
            </span>
          ) : null}
          {workspace.changes ? (
            <span className="rounded bg-surface-muted px-1.5 py-px font-mono text-[10.5px] uppercase text-text-muted">
              {workspace.changes.source}
            </span>
          ) : null}
        </div>

        <div className="flex shrink-0 items-center gap-1">
          <div className="inline-flex overflow-hidden rounded border border-border text-[11px]">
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
          {selectedPath ? (
            <button
              type="button"
              className="rounded border border-border bg-surface-soft px-2 py-0.5 text-[11px] text-text-secondary transition-colors hover:bg-surface-muted hover:text-text-primary"
              onClick={() => void openFile(sessionId, selectedPath)}
            >
              打开源码
            </button>
          ) : null}
          <IconButton
            icon="refresh"
            label="刷新变更列表"
            title="刷新变更列表"
            onClick={() => {
              void refreshChanges(sessionId)
              if (selectedPath) void selectDiffFile(sessionId, selectedPath)
            }}
            className="h-6 w-6"
          />
        </div>
      </div>

      {/* 文件变更选择条 */}
      {files.length > 0 ? (
        <div className="flex max-h-[136px] shrink-0 flex-col gap-px overflow-y-auto border-b border-border bg-sidebar-bg/40 p-1.5">
          {files.map((file) => {
            const badge = STATUS_BADGE[file.status] ?? {
              label: 'M',
              color: 'text-text-muted',
            }
            const active = file.path === selectedPath
            return (
              <button
                key={file.path}
                type="button"
                className={cn(
                  'flex w-full items-center gap-2 rounded-md px-2 py-1 text-left text-[12px] transition-colors',
                  active
                    ? 'bg-surface-muted font-medium text-text-primary'
                    : 'text-text-secondary hover:bg-surface-muted/60 hover:text-text-primary'
                )}
                onClick={() => void selectDiffFile(sessionId, file.path)}
              >
                <span
                  className={cn(
                    'w-3 shrink-0 font-mono text-[11px] font-bold',
                    badge.color
                  )}
                >
                  {badge.label}
                </span>
                <FileTypeBadge path={file.path} />
                <span className="min-w-0 flex-1 truncate font-mono text-[12px]">
                  {file.path}
                </span>
                {file.isBinary ? (
                  <span className="shrink-0 font-mono text-[11px] text-text-muted">
                    binary
                  </span>
                ) : (
                  <span className="shrink-0 font-mono text-[11px] tabular-nums">
                    {file.insertions > 0 ? (
                      <span className="text-success">+{file.insertions}</span>
                    ) : null}
                    {file.insertions > 0 && file.deletions > 0 ? ' ' : null}
                    {file.deletions > 0 ? (
                      <span className="text-danger">-{file.deletions}</span>
                    ) : null}
                  </span>
                )}
              </button>
            )
          })}
        </div>
      ) : null}

      {/* Diff 主体 */}
      {workspace.changesLoading && files.length === 0 ? (
        <div className="flex flex-1 items-center justify-center text-[12.5px] text-text-muted">
          正在检查工作区变更…
        </div>
      ) : files.length === 0 ? (
        <div className="flex flex-1 items-center justify-center text-[12.5px] text-text-muted">
          当前工作区暂无未提交变更
        </div>
      ) : diffDoc?.loading && !diff ? (
        <div className="flex flex-1 items-center justify-center text-[12.5px] text-text-muted">
          正在加载 {selectedPath} 变更对比…
        </div>
      ) : diffDoc?.error ? (
        <div className="flex flex-1 items-center justify-center px-4 text-center text-[12.5px] text-danger">
          {diffDoc.error}
        </div>
      ) : diff?.isBinary ? (
        <div className="flex flex-1 items-center justify-center px-4 text-center text-[12.5px] text-text-muted">
          二进制文件不支持文本 Diff 对比
        </div>
      ) : diff?.source === 'session' &&
        !diff.originalContent &&
        diff.unifiedDiff ? (
        <pre className="m-0 min-h-0 flex-1 overflow-auto p-3 font-mono text-[12px] leading-relaxed text-code-text">
          {diff.unifiedDiff}
        </pre>
      ) : (
        <div ref={containerRef} className="min-h-0 flex-1 overflow-hidden" />
      )}
    </div>
  )
}
