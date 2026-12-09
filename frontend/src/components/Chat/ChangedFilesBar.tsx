import { useEffect, useState } from 'react'
import { cn } from '../../lib/utils'
import {
  selectSessionWorkspace,
  useWorkspaceStore,
} from '../../store/workspace'
import { FileTypeBadge } from '../ui/FileTypeBadge'
import { Icon } from '../ui/Icon'

const STATUS_LETTER: Record<string, { label: string; color: string }> = {
  added: { label: 'A', color: 'text-success' },
  untracked: { label: 'U', color: 'text-success' },
  modified: { label: 'M', color: 'text-warning' },
  deleted: { label: 'D', color: 'text-danger' },
  renamed: { label: 'R', color: 'text-link' },
}

export function ChangedFilesBar({ sessionId }: { sessionId: string }) {
  const workspace = useWorkspaceStore((state) =>
    selectSessionWorkspace(state, sessionId)
  )
  const refreshChanges = useWorkspaceStore((s) => s.refreshChanges)
  const openDiff = useWorkspaceStore((s) => s.openDiff)
  const openFile = useWorkspaceStore((s) => s.openFile)

  const [expanded, setExpanded] = useState(false)

  useEffect(() => {
    void refreshChanges(sessionId)
  }, [refreshChanges, sessionId])

  const changes = workspace.changes
  if (!changes || changes.files.length === 0) {
    return null
  }

  const fileCount = changes.files.length

  return (
    <div className="shrink-0 px-[var(--layout-page-padding-x)] pt-1">
      <div className="mx-auto w-full max-w-[var(--layout-content-max-width)]">
        <div className="overflow-hidden rounded-xl border border-border bg-surface-soft/85">
          {expanded ? (
            <div className="max-h-[168px] overflow-y-auto border-b border-border/80 px-2 py-1.5">
              <div className="space-y-px">
                {changes.files.map((file) => {
                  const status = STATUS_LETTER[file.status] ?? {
                    label: 'M',
                    color: 'text-text-muted',
                  }
                  return (
                    <div
                      key={file.path}
                      className="group flex h-7 items-center gap-2 rounded-md px-2 text-[12px] transition-colors hover:bg-surface-muted/70"
                    >
                      <span
                        className={cn(
                          'w-3 shrink-0 font-mono text-[11px] font-bold',
                          status.color
                        )}
                      >
                        {status.label}
                      </span>
                      <button
                        type="button"
                        className="flex min-w-0 flex-1 items-center gap-1.5 text-left"
                        onClick={() => void openDiff(sessionId, file.path)}
                        title={`查看 ${file.path} Diff`}
                      >
                        <FileTypeBadge path={file.path} />
                        <span className="min-w-0 truncate font-mono text-[12px] text-text-secondary group-hover:text-text-primary">
                          {file.path}
                        </span>
                      </button>
                      {file.isBinary ? (
                        <span className="shrink-0 font-mono text-[11px] text-text-muted">
                          binary
                        </span>
                      ) : (
                        <span className="shrink-0 font-mono text-[11px] tabular-nums">
                          {file.insertions > 0 ? (
                            <span className="text-success">
                              +{file.insertions}
                            </span>
                          ) : null}
                          {file.insertions > 0 && file.deletions > 0
                            ? ' '
                            : null}
                          {file.deletions > 0 ? (
                            <span className="text-danger">
                              -{file.deletions}
                            </span>
                          ) : null}
                        </span>
                      )}
                      {file.status !== 'deleted' ? (
                        <button
                          type="button"
                          className="shrink-0 rounded px-1.5 py-0.5 text-[11px] text-text-muted opacity-0 transition-opacity hover:bg-surface-muted hover:text-text-primary group-hover:opacity-100"
                          onClick={() => void openFile(sessionId, file.path)}
                        >
                          源码
                        </button>
                      ) : null}
                    </div>
                  )
                })}
              </div>
            </div>
          ) : null}

          <div className="flex h-9 items-center justify-between gap-2 px-3 text-[12.5px]">
            <button
              type="button"
              className="flex min-w-0 items-center gap-2 text-left text-text-secondary transition-colors hover:text-text-primary"
              onClick={() => setExpanded((v) => !v)}
              aria-expanded={expanded}
            >
              <span className="font-medium text-text-primary">
                {fileCount} {fileCount === 1 ? 'file' : 'files'} changed
              </span>
              <span className="font-mono text-[12px] tabular-nums">
                {changes.totalInsertions > 0 ? (
                  <span className="text-success">
                    +{changes.totalInsertions}
                  </span>
                ) : null}
                {changes.totalInsertions > 0 && changes.totalDeletions > 0
                  ? ' '
                  : null}
                {changes.totalDeletions > 0 ? (
                  <span className="text-danger">-{changes.totalDeletions}</span>
                ) : null}
              </span>
              <Icon
                name="chevron-right"
                size={13}
                className={cn(
                  'shrink-0 text-text-muted transition-transform duration-150',
                  expanded && '-rotate-90'
                )}
              />
            </button>

            <button
              type="button"
              className="inline-flex h-6 shrink-0 items-center gap-1.5 rounded-md border border-border bg-surface px-2.5 text-[12px] font-medium text-text-primary transition-colors hover:border-border-strong hover:bg-surface-muted"
              onClick={() => void openDiff(sessionId)}
            >
              <Icon
                name="file-text"
                size={12}
                className="text-text-secondary"
              />
              <span>Review</span>
            </button>
          </div>
        </div>
      </div>
    </div>
  )
}
