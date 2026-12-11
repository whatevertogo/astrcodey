import { useCallback, useEffect, useRef, useState } from 'react'
import * as api from '../../services/api'
import type { WorkspaceTreeEntryDto } from '../../services/generated'
import { useDismissOnOutsideClick } from '../../hooks/useDismissOnOutsideClick'
import { cn, projectNameFromDir } from '../../lib/utils'
import { FileTypeBadge } from '../ui/FileTypeBadge'
import { Icon, IconButton } from '../ui'

interface PathBreadcrumbProps {
  sessionId: string
  workingDir: string | null
  path: string
  dirty?: boolean
  saving?: boolean
  onSelectFile: (path: string) => void
  onSave?: () => void
  onReload?: () => void
  onOpenDiff?: () => void
}

export function PathBreadcrumb({
  sessionId,
  workingDir,
  path,
  dirty = false,
  saving = false,
  onSelectFile,
  onSave,
  onReload,
  onOpenDiff,
}: PathBreadcrumbProps) {
  const segments = path.split('/').filter(Boolean)
  const rootLabel = workingDir ? projectNameFromDir(workingDir) : 'workspace'
  const [openDir, setOpenDir] = useState<string | null>(null)
  const [entries, setEntries] = useState<WorkspaceTreeEntryDto[]>([])
  const [loading, setLoading] = useState(false)
  const menuRef = useRef<HTMLDivElement>(null)
  const mountedRef = useRef(true)
  const requestSeqRef = useRef(0)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      requestSeqRef.current += 1
    }
  }, [])

  const closeMenu = useCallback(() => {
    requestSeqRef.current += 1
    setOpenDir(null)
    setLoading(false)
  }, [])

  useDismissOnOutsideClick(menuRef, openDir != null, closeMenu)

  const openDirectoryMenu = (dirPath: string) => {
    if (openDir === dirPath) {
      closeMenu()
      return
    }
    const seq = ++requestSeqRef.current
    setOpenDir(dirPath)
    setLoading(true)
    setEntries([])
    api
      .getWorkspaceTree(sessionId, { path: dirPath || undefined, depth: 1 })
      .then((res) => {
        if (!mountedRef.current || requestSeqRef.current !== seq) return
        setEntries(res.entries)
      })
      .catch(() => {
        if (!mountedRef.current || requestSeqRef.current !== seq) return
        setEntries([])
      })
      .finally(() => {
        if (!mountedRef.current || requestSeqRef.current !== seq) return
        setLoading(false)
      })
  }

  return (
    <div className="relative flex h-8 shrink-0 items-center justify-between gap-2 border-b border-border bg-editor-bg px-3 text-[12px] text-text-muted">
      <div className="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto">
        <button
          type="button"
          className="shrink-0 rounded px-1 py-0.5 text-text-muted transition-colors hover:bg-surface-muted hover:text-text-primary"
          onClick={() => openDirectoryMenu('')}
          title={workingDir ?? rootLabel}
        >
          {rootLabel}
        </button>
        {segments.map((segment, index) => {
          const isLast = index === segments.length - 1
          const dirPrefix = segments.slice(0, index + 1).join('/')
          return (
            <span
              key={`${dirPrefix}:${index}`}
              className="flex shrink-0 items-center gap-1"
            >
              <span className="text-text-muted/50">›</span>
              {isLast ? (
                <span className="inline-flex items-center gap-1.5 font-medium text-text-primary">
                  <FileTypeBadge path={path} />
                  <span>{segment}</span>
                </span>
              ) : (
                <button
                  type="button"
                  className={cn(
                    'rounded px-1 py-0.5 transition-colors hover:bg-surface-muted hover:text-text-primary',
                    openDir === dirPrefix &&
                      'bg-surface-muted text-text-primary'
                  )}
                  onClick={() => openDirectoryMenu(dirPrefix)}
                >
                  {segment}
                </button>
              )}
            </span>
          )
        })}
      </div>

      <div className="flex shrink-0 items-center gap-1">
        {dirty && onSave ? (
          <button
            type="button"
            disabled={saving}
            onClick={onSave}
            className="inline-flex h-6 items-center gap-1 rounded bg-accent-soft px-2 text-[11px] font-medium text-accent transition-colors hover:brightness-110 disabled:opacity-50"
            title="保存文件 (Ctrl+S)"
          >
            {saving ? '保存中…' : '保存'}
          </button>
        ) : null}
        {onOpenDiff ? (
          <IconButton
            icon="diff"
            label="查看变更对比"
            title="在 Diff Review 中打开"
            onClick={onOpenDiff}
            className="h-6 w-6"
          />
        ) : null}
        {onReload ? (
          <IconButton
            icon="refresh"
            label="重新加载文件"
            title="从磁盘重载"
            onClick={onReload}
            className="h-6 w-6"
          />
        ) : null}
      </div>

      {openDir != null && (
        <div
          ref={menuRef}
          className="absolute left-3 top-8 z-50 max-h-[300px] min-w-[220px] max-w-[340px] overflow-y-auto rounded-lg border border-border-strong bg-surface p-1 shadow-surface-lg"
        >
          {loading ? (
            <div className="px-2.5 py-2 text-[12px] text-text-muted">
              加载中…
            </div>
          ) : entries.length === 0 ? (
            <div className="px-2.5 py-2 text-[12px] text-text-muted">
              目录为空
            </div>
          ) : (
            entries.map((entry) => (
              <button
                key={entry.path}
                type="button"
                className={cn(
                  'flex w-full items-center gap-2 rounded-md px-2 py-1 text-left text-[12px] transition-colors hover:bg-surface-muted',
                  entry.path === path
                    ? 'bg-surface-muted font-medium text-text-primary'
                    : 'text-text-secondary hover:text-text-primary'
                )}
                onClick={() => {
                  if (entry.kind === 'directory') {
                    openDirectoryMenu(entry.path)
                  } else {
                    closeMenu()
                    onSelectFile(entry.path)
                  }
                }}
              >
                {entry.kind === 'directory' ? (
                  <Icon
                    name="folder"
                    size={13}
                    className="shrink-0 text-text-muted"
                  />
                ) : (
                  <FileTypeBadge path={entry.path} />
                )}
                <span className="min-w-0 flex-1 truncate">{entry.name}</span>
              </button>
            ))
          )}
        </div>
      )}
    </div>
  )
}
